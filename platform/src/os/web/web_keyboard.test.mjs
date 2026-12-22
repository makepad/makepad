// Exercise the packaged browser handlers with a synchronous WASM reply and a small DOM.
const harness = await import("makepad-web-test").catch(() => null);
const {test} = harness ?? await import("node:test");
const assert = harness?.assert ?? (await import("node:assert/strict")).default;
const read = harness?.read_text ?? (await import("node:fs")).readFileSync;
const sources = ["./a11y.js", "./web.js"].map(file => read(new URL(file, import.meta.url), "utf8")
    .replace(/^import .*\n/gm, "").replace(/^export /gm, ""));
// The packer places both classes in one scope. Give each test its own host and document.
const load = new Function("WasmBridge", "window", "document", "navigator", "console", "location", "ResizeObserver",
    sources.join("\n") + "\nreturn {MakepadA11y, WasmWebBrowser, makepad_use_renderstack_keyboard, makepad_is_touch_mac, makepad_measure_fold,"
    + " makepad_normalize_display_rotation, makepad_rotate_safe_area_insets, makepad_physical_to_logical_point,"
    + " makepad_logical_to_physical_point, makepad_physical_to_logical_delta, makepad_turn_rect};");

class Element extends EventTarget {
    constructor(tag, doc) {
        super();
        this.document = doc;
        this.tagName = tag.toUpperCase();
        this.style = {};
        this.dataset = {};
        this.attributes = new Map();
        this.value = "";
        this.selectionStart = this.selectionEnd = 0;
        this.focusCount = 0;
    }
    appendChild(el) { el.parentElement = this; return el; }
    replaceChildren() {}
    remove() {
        this.parentElement = null;
        if (this.document.activeElement === this) this.document.activeElement = this.document.body;
    }
    contains(el) { return !!el && (el === this || this.contains(el.parentElement)); }
    setAttribute(name, value) { this.attributes.set(name, value); }
    getAttribute(name) { return this.attributes.get(name) ?? null; }
    hasAttribute(name) { return this.attributes.has(name); }
    focus() {
        const doc = this.document, previous = doc.activeElement;
        this.focusCount++;
        if (previous && previous !== this) {
            doc.activeElement = doc.body;
            previous.dispatchEvent(new Event("blur"));
            // As in a browser, a blur handler that moves the focus keeps it.
            if (doc.activeElement !== doc.body) return;
        }
        doc.activeElement = this;
        this.dispatchEvent(new Event("focus"));
    }
    select() { this.focus(); }
    // Reports the write at once: the earliest a browser could, and the case a text sync guards.
    setSelectionRange(start, end, direction) {
        Object.assign(this, {selectionStart: start, selectionEnd: end, selectionDirection: direction});
        this.dispatchEvent(new Event("select"));
    }
    getBoundingClientRect() { return {left: 20, top: 30, width: 300, height: 200}; }
}

function fire(target, type, fields = {}) {
    const event = Object.assign(new Event(type, {cancelable: true}), fields);
    target.dispatchEvent(event);
    return event;
}

// What the window's listeners get for an event on another element of the page.
function fireVia(win, target, type, fields = {}) {
    const event = Object.assign(new Event(type, {cancelable: true}), fields);
    Object.defineProperty(event, "target", {value: target});
    win.dispatchEvent(event);
    return event;
}

// `renderstack`: the in-app soft keyboard is the input path (a touch browser); `a11y`: the
// semantic mirror is on.
function browser(navigator = {}, {renderstack = false, a11y = true} = {}) {
    const doc = Object.assign(new EventTarget(), {createElement: tag => new Element(tag, doc), hasFocus: () => true});
    doc.body = doc.createElement("body");
    const win = Object.assign(new EventTarget(), {origin: "null", scrollX: 0, scrollY: 0});
    const {WasmWebBrowser, MakepadA11y} = load(class {}, win, doc, navigator, {}, {search: ""}, class {observe() {}});
    const canvas = doc.body.appendChild(doc.createElement("canvas"));
    const messages = [];
    const app = Object.assign(Object.create(WasmWebBrowser.prototype), {
        canvas, handlers: {}, touch_starts: new Map(), key_focus_takes_text: false,
        use_renderstack_keyboard: renderstack,
        msg_class: {a11y: {states: {editable: 1n}, actions: {replace_text: 1, focus: 2, set_text_selection: 4, press: 8},
            roles: {1: "textbox", 2: "button"}, roleNames: {1: "text_area"}, encodeAction: (...action) => action}},
        to_wasm: new Proxy({}, {get: (_, type) => args => messages.push([type, args])}),
        do_wasm_pump() { this.onPump?.(messages.at(-1)?.[0]); },
        resume_audio_from_gesture() {},
    });
    app.a11y = new MakepadA11y(app, a11y);
    app.ensure_ime_input();
    if (renderstack) app.bind_keyboard();
    app.bind_mouse_and_touch();
    app.bind_clipboard();
    canvas.focus();
    const update = (focus = 0n, fields = {}) => app.a11y.apply(0,
        {focus, root: 0n, removed: [], nodes: [], notifications: [], ...fields});
    const textNode = (actions = 1) => ({id: 3n, role: 1, states: 1n, actions, bounds: {x: 0, y: 0, w: 70, h: 40},
        children: [], relations: [], value: "hello", text: {content: "hello", selection: [0, 0]}});
    // The mirror's own element with its listeners. `actions` 1 edits; 2 adds focus, 4 selection.
    function semanticField(actions = 1) {
        const node = textNode(actions);
        const el = app.a11y.layer.appendChild(app.a11y.create(node));
        app.a11y.elements.set(3n, el);
        app.a11y.nodes.set(3n, node);
        return el;
    }
    return {app, messages, win, doc, canvas, ime: app.ime_input, update, textNode, semanticField};
}

test("ime_input_typing_emoji_deadkey_cjk_enter_tab_altgr", () => {
    const {app, messages, ime} = browser();
    const key = (type, key, keyCode, mods = {}) => fire(ime, type, {key, keyCode, ...mods});
    const input = (value, composing = false) => { ime.value = value; fire(ime, "input", {isComposing: composing}); };
    const texts = () => messages.filter(([type]) => type === "ToWasmTextInput").map(([, args]) => args);
    input("a"); input("😀");
    assert.equal(key("keydown", "Dead", 222).defaultPrevented, false);
    input("é");
    fire(ime, "compositionstart");
    assert.equal(key("keydown", "Enter", 229, {isComposing: true}).defaultPrevented, false);
    input("日", true); input("日本", true);
    fire(ime, "compositionend", {data: "日本"}); fire(ime, "input");
    assert.deepEqual(texts(), ["a", "😀", "é", "日本"].map(input => ({was_paste: false, replace_last: false, input})));
    for (const [name, code] of [["Enter", 13], ["Tab", 9], ["Backspace", 8], ["Delete", 46], ["ArrowLeft", 37]]) {
        assert.ok(key("keydown", name, code, {shiftKey: name === "Tab"}).defaultPrevented);
        key("keyup", name, code);
        assert.deepEqual(messages.slice(-2).map(([type, {key}]) => [type, key.key_code]),
            [["ToWasmKeyDown", code], ["ToWasmKeyUp", code]]);
    }
    key("keydown", "Process", 229);
    input("\n");
    assert.deepEqual(messages.slice(-2).map(([type, {key}]) => [type, key.key_code]), [["ToWasmKeyDown", 13], ["ToWasmKeyUp", 13]]);
    assert.equal(texts().length, 4, "Enter produces no additional text event");
    for (const mods of [{ctrlKey: true, altKey: true}, {ctrlKey: true, getModifierState: name => name === "AltGraph"}]) {
        assert.equal(key("keydown", "@", 81, mods).defaultPrevented, false);
    }
    for (const letter of ["c", "x", "v", "r", "w", "t", "n", "q", "l"]) {
        assert.equal(key("keydown", letter, letter.charCodeAt(0), {metaKey: true}).defaultPrevented, false);
    }
    app.FromWasmShowTextIME({x: 4, y: 8});
    assert.deepEqual([ime.style.left, ime.style.top], ["24px", "38px"]);
    app.FromWasmHideTextIME();
    assert.deepEqual([ime.style.left, ime.style.top], ["-100px", "-100px"]);
    fire(ime, "compositionstart"); ime.value = "draft"; fire(ime, "blur");
    assert.equal(app.ime_composing, false);
    assert.equal(ime.value, "");
    app.remove_ime_input();
    assert.equal(ime.parentElement, null);
});

function clipboard() {
    const values = new Map();
    return {values, setData(type, value) { values.set(type, value); }, getData(type) { return values.get(type) ?? ""; }};
}

test("clipboard_a11y_copy_cut_paste_and_semantic_passthrough", () => {
    const {doc, app, ime, messages, semanticField} = browser();
    const data = clipboard();
    const send = type => fire(doc, type, {clipboardData: data});
    app.onPump = type => {
        if (type === "ToWasmTextCopy" || type === "ToWasmTextCut")
            app.FromWasmTextCopyResponse({response: "hello", html: "<b>hello</b>", markdown: "**hello**"});
    };
    assert.ok(send("beforecopy").defaultPrevented);
    assert.equal(send("beforecut").defaultPrevented, false);
    app.key_focus_takes_text = true;
    ime.focus();
    assert.ok(send("beforecut").defaultPrevented);
    for (const [type, message] of [["copy", "ToWasmTextCopy"], ["cut", "ToWasmTextCut"]]) {
        data.values.clear();
        assert.ok(send(type).defaultPrevented);
        assert.equal(messages.at(-1)[0], message);
        assert.deepEqual(Object.fromEntries(data.values), {"text/plain": "hello", "text/html": "<b>hello</b>", "text/markdown": "**hello**"});
    }
    // The app writes nothing (a collapsed caret): the browser's clipboard is left alone,
    // also right after a copy that did write.
    const reply = app.onPump, before = Object.fromEntries(data.values);
    app.onPump = null;
    for (const [type, message] of [["copy", "ToWasmTextCopy"], ["cut", "ToWasmTextCut"]]) {
        assert.equal(send(type).defaultPrevented, false, "an empty " + type + " is left to the browser");
        assert.equal(messages.at(-1)[0], message);
        assert.deepEqual(Object.fromEntries(data.values), before, "an empty " + type + " keeps the clipboard");
    }
    app.onPump = reply;
    messages.length = 0;
    assert.ok(send("paste").defaultPrevented);
    assert.deepEqual(messages, [
        ["ToWasmPasteFlavours", {text: "hello", html: "<b>hello</b>", markdown: "**hello**"}],
        ["ToWasmTextInput", {was_paste: true, replace_last: false, input: "hello"}],
    ]);
    messages.length = 0;
    data.values.delete("text/plain");
    send("paste");
    assert.deepEqual(messages.map(([type]) => type), ["ToWasmPasteFlavours"]);
    messages.length = 0;
    for (const el of [semanticField(), doc.body.appendChild(doc.createElement("input"))]) {
        el.focus();
        for (const type of ["beforecopy", "beforecut", "copy", "cut", "paste"]) assert.equal(send(type).defaultPrevented, false);
        assert.equal(messages.length, 0);
    }
    app.a11y.enabled = false;
    app.detect = {};
    app.bind_keyboard();
    for (const [letter, op] of [["c", "ToWasmTextCopy"], ["x", "ToWasmTextCut"]]) {
        messages.length = 0;
        const keyCode = letter.toUpperCase().charCodeAt(0);
        const event = fire(app.text_area, "keydown", {key: letter, keyCode, ctrlKey: true});
        assert.equal(event.defaultPrevented, false);
        assert.deepEqual(messages.map(([type]) => type), [op, "ToWasmKeyDown"]);
    }
});

test("clipboard_read_outside_a_paste_reads_in_the_gesture_and_a_paste_key_waits_for_its_paste", async () => {
    let reads = 0, text = "pasted";
    const nav = {clipboard: {readText() {
        reads++;
        return text === null ? Promise.reject(Error("NotAllowedError")) : Promise.resolve(text);
    }}};
    const {doc, app, ime, win, messages} = browser(nav);
    const tick = () => new Promise(resolve => setTimeout(resolve, 0));
    const flavours = () => messages.filter(([type]) => type === "ToWasmPasteFlavours").map(([, args]) => args);
    // A Paste button's tap: the page reads in the turn that asked, inside the gesture.
    app.FromWasmReadClipboard();
    assert.equal(reads, 1, "read in the turn that asked");
    await tick();
    assert.deepEqual(flavours(), [{text: "pasted", html: "", markdown: ""}]);
    // Where the page may not read (an opaque frame without clipboard-read) the reads still get
    // their answer, empty.
    messages.length = 0;
    text = null;
    app.FromWasmReadClipboard();
    await tick();
    assert.deepEqual(flavours(), [{text: "", html: "", markdown: ""}]);
    // Asked in a paste shortcut's key: the paste event that follows answers, and the page never
    // reads by itself (no second prompt).
    messages.length = 0;
    ime.focus();
    win.event = {type: "keydown", metaKey: true, ctrlKey: false, key: "v", code: "KeyV"};
    app.FromWasmReadClipboard();
    win.event = undefined;
    const data = clipboard();
    data.setData("text/plain", "hello");
    fire(doc, "paste", {clipboardData: data});
    await tick();
    assert.equal(reads, 2, "no read of its own");
    assert.deepEqual(flavours().map(f => f.text), ["hello"]);
    // A paste key that brings no paste event still answers, empty.
    messages.length = 0;
    win.event = {type: "keydown", ctrlKey: true, key: "V", code: "KeyV"};
    app.FromWasmReadClipboard();
    win.event = undefined;
    await tick();
    assert.equal(reads, 2);
    assert.deepEqual(flavours(), [{text: "", html: "", markdown: ""}]);
});

test("web_js_file_drop_hover_on_linux_firefox_types_and_overlay_dragleave", async () => {
    const {app, messages, doc, win, canvas} = browser();
    const field = doc.body.appendChild(doc.createElement("textarea"));
    field.focus();
    // Model an overlay that stops bubbling. Only window capture listeners see its drag.
    const listen = win.addEventListener.bind(win);
    win.addEventListener = (type, handler, options) => {
        if (options === true || options?.capture) listen(type, handler, options);
    };
    app.bind_file_drop();
    const send = (target, type, dataTransfer, relatedTarget = null) =>
        fireVia(win, target, type, {dataTransfer, relatedTarget, clientX: 26, clientY: 38, shiftKey: true});
    const position = {x: 6, y: 8, modifiers: 1};
    for (const type of ["Files", "application/x-moz-file"]) {
        const dt = {files: [], items: [], types: [type]};
        assert.ok(send(canvas, "dragenter", dt).defaultPrevented);
        assert.equal(dt.dropEffect, "copy");
        send(canvas, "dragleave", dt, field);
        dt.dropEffect = "none";
        assert.ok(send(field, "dragover", dt).defaultPrevented);
        assert.equal(dt.dropEffect, "copy");
        send(field, "dragleave", null);
        send(field, "dragleave", null);
        assert.deepEqual(messages.splice(0), [false, false, true].map(left =>
            ["ToWasmFileDrag", {...position, file_count: 1, left}]));
    }

    const text = {types: ["text/plain"], items: [{kind: "string"}], dropEffect: "move"};
    for (const type of ["dragenter", "dragover", "dragleave", "drop"]) {
        assert.equal(send(field, type, text).defaultPrevented, false);
    }
    assert.equal(text.dropEffect, "move");
    assert.deepEqual(messages, []);

    const bytes = Uint8Array.of(42).buffer;
    const file = {name: "image.png", type: "image/png", size: 1, arrayBuffer: async () => bytes};
    app.FromWasmSetVirtualFileLimits({max_file_size: 1, max_total_size: 1});
    const items = [{kind: "string"}, {kind: "file", getAsFile: () => null},
        {kind: "file", getAsFile: () => file}];
    for (const files of [[], [{...file, name: "primary.png"}]]) {
        const dt = {files, items};
        send(field, "dragover", dt);
        assert.deepEqual(messages.splice(0), [
            ["ToWasmFileDrag", {...position, file_count: files.length || 2, left: false}],
        ]);
        assert.ok(send(field, "drop", dt).defaultPrevented);
        send(field, "dragleave", dt);
        // A browser stops exposing the transfer once the drop handler returns.
        dt.files = dt.items = [];
        await new Promise(resolve => setTimeout(resolve, 0));
        const name = files.length ? "primary.png" : file.name;
        assert.deepEqual(messages.splice(0), [
            ["ToWasmFileDrop", {...position, files: [{name, mime: file.type, bytes}]}],
        ]);
    }
});

test("opaque_origin_programmatic_copy_uses_exec_command", async () => {
    let touches = 0;
    const {doc, app, canvas, messages, semanticField} = browser({get clipboard() { touches++; throw Error("opaque clipboard"); }});
    const data = clipboard();
    // Every copy fails on the page's own selection and succeeds from the temporary textarea.
    let attempts = 0, copiedFrom = null;
    doc.execCommand = cmd => {
        assert.equal(cmd, "copy");
        if (++attempts % 2) return false;
        copiedFrom = doc.activeElement;
        return fire(doc, "copy", {clipboardData: data}).defaultPrevented;
    };
    const result = app.FromWasmCopyToClipboard({text: "abc", html: "<p>abc</p>"});
    assert.equal(attempts, 2, "both attempts run in the current gesture");
    assert.equal(await result, true);
    assert.deepEqual(Object.fromEntries(data.values), {"text/plain": "abc", "text/html": "<p>abc</p>"});
    assert.equal(touches, 0);
    assert.equal(app.programmatic_copy, null);
    assert.equal(doc.activeElement, canvas);

    // The copy runs inside a wasm pump. Focus going back to a semantic node is not the user's:
    // no focus action (a pump inside that pump), and a touch drag's text-focus latch stays.
    const field = semanticField(3);
    field.focus();
    assert.equal(messages.at(-1)[0], "ToWasmA11yAction", "a user focus does send the action");
    app.a11y.suppressTextFocus = true;
    messages.length = 0;
    let pumps = 0;
    app.onPump = () => pumps++;
    data.values.clear();
    assert.equal(await app.FromWasmCopyToClipboard({text: "def"}), true);
    assert.deepEqual(Object.fromEntries(data.values), {"text/plain": "def"});
    assert.equal(doc.activeElement, field, "focus returns to the semantic node");
    assert.deepEqual([messages.length, pumps, app.a11y.suppressTextFocus], [0, 0, true],
        "restoring focus sends no action, pumps nothing and keeps the latch");

    // Without the mirror the hidden textarea refocuses itself on blur. During a copy it leaves
    // the temporary textarea its focus, and gets its own back once.
    app.a11y.enabled = false;
    app.detect = {};
    app.bind_keyboard();
    const legacy = app.text_area, focused = legacy.focusCount;
    assert.equal(await app.FromWasmCopyToClipboard({text: "ghi"}), true);
    assert.equal(copiedFrom !== legacy && copiedFrom.value, "ghi", "the copy runs from the temporary textarea");
    assert.equal(doc.activeElement, legacy);
    assert.equal(legacy.focusCount, focused + 1, "the hidden textarea is focused again once");
    assert.equal(app.programmatic_copy, null);
});

const touch = (x, y, identifier = 1) => ({clientX: x, clientY: y, pageX: x, pageY: y, identifier});
const sendTouch = (canvas, type, changedTouches, touches) => fire(canvas, type, {changedTouches, touches});

test("pointer_and_touch_pump_before_sync_focus", () => {
    const {app, canvas, win, doc, semanticField} = browser();
    const sequence = [];
    app.onPump = type => sequence.push([type, !!(app.defer_focus_sync || app.touch_active)]);
    app.a11y.focusKeyboard = (fromUser, point) => sequence.push(["focus", fromUser, point]);
    const mouse = {clientX: 24, clientY: 38, pageX: 24, pageY: 38, button: 0};
    fire(canvas, "mousedown", mouse); fire(win, "mouseup", mouse); fire(win, "mouseup", mouse);
    const finger = touch(24, 38);
    sendTouch(canvas, "touchstart", [finger], [finger]); sendTouch(canvas, "touchend", [finger], []);
    const focus = ["focus", true, {x: 4, y: 8}];
    assert.deepEqual(sequence, [["ToWasmMouseDown", true], focus, ["ToWasmMouseUp", true], focus,
        ["ToWasmMouseUp", false], ["ToWasmTouchUpdate", true], ["ToWasmTouchUpdate", true], focus]);

    // The release of a canvas press can miss the window: it lands on a semantic text input, which
    // keeps its own mouse events, or outside the page. A later click on another element of the
    // host page then takes no focus here.
    const field = semanticField(), outside = doc.body.appendChild(doc.createElement("input"));
    for (const release of ["on a semantic input", "outside the page"]) {
        sequence.length = 0;
        fire(canvas, "mousedown", mouse);
        if (release === "on a semantic input") {
            fire(field, "mouseup", mouse);
            assert.equal(app.mouse_down_on_canvas, false, "a release on a semantic input ends the canvas press");
        }
        fireVia(win, outside, "mousedown", mouse); fireVia(win, outside, "mouseup", mouse);
        assert.deepEqual(sequence, [["ToWasmMouseDown", true], focus, ["ToWasmMouseUp", false]],
            "release " + release + ": the next click elsewhere takes no focus");
    }
});

test("touch_drag_cancel_and_tap_focus_behavior", () => {
    const {app, doc, canvas, ime, update, semanticField} = browser();
    const a = touch(25, 38), b = touch(28, 42), second = touch(30, 40, 2);
    function reset() {
        app.key_focus_takes_text = false;
        canvas.focus();
        app.a11y.focus = 0n;
        app.a11y.suppressTextFocus = false;
        app.onPump = () => {
            app.FromWasmKeyFocusTakesText({takes_text: true});
            update();
        };
    }
    for (const gesture of ["drag", "end-beyond-slop", "multi", "touchcancel", "touchleave", "tap"]) {
        reset();
        sendTouch(canvas, "touchstart", [a], [a]);
        assert.equal(doc.activeElement, canvas);
        if (gesture === "drag") sendTouch(canvas, "touchmove", [b], [b]);
        if (gesture === "multi") {
            sendTouch(canvas, "touchstart", [second], [a, second]);
            sendTouch(canvas, "touchend", [second], [a]);
        }
        assert.equal(ime.focusCount, 0);
        const end = gesture === "touchleave" || gesture === "touchcancel" ? gesture : "touchend";
        sendTouch(canvas, end, [gesture === "end-beyond-slop" ? b : a], []);
        assert.equal(doc.activeElement, gesture === "tap" ? ime : canvas);
        update();
        assert.equal(ime.focusCount, gesture === "tap" ? 1 : 0, gesture + " trailing frame");
    }
    const field = semanticField();
    for (const type of ["touch", "mouse"]) {
        reset();
        const count = field.focusCount;
        app.onPump = () => app.FromWasmKeyFocusTakesText({takes_text: true});
        if (type === "touch") {
            app.onPump = null;
            sendTouch(canvas, "touchstart", [a], [a]);
            app.onPump = () => app.FromWasmKeyFocusTakesText({takes_text: true});
            sendTouch(canvas, "touchend", [a], []);
        } else fire(canvas, "mousedown", a);
        assert.equal(doc.activeElement, field);
        assert.equal(field.focusCount, count + 1);
        assert.equal(ime.focusCount, 1, "no intermediate IME focus on the way to a semantic input");
    }
});

test("full_update_restore_focus_keyless_keydown_and_text_sync_echo", () => {
    const {app, doc, canvas, ime, messages, update, textNode} = browser();
    const tree = full => update(3n, {full, root: 3n, nodes: [textNode(7)]});
    const actions = () => messages.filter(([type]) => type === "ToWasmA11yAction").map(([, {bytes}]) => bytes.slice(2));

    // A click in a frame that has no system focus yet forces the focus. A full rebuild that
    // arrives before the frame has focus still owes it to the rebuilt node.
    doc.hasFocus = () => false;
    app.key_focus_takes_text = true;
    tree(false);
    const old = app.a11y.elements.get(3n);
    assert.equal(doc.activeElement, canvas, "an unfocused frame takes no focus by itself");
    app.a11y.focusKeyboard(true, {x: 5, y: 8});
    assert.equal(doc.activeElement, old);
    tree(true);
    const el = app.a11y.elements.get(3n);
    assert.notEqual(el, old);
    assert.equal(doc.activeElement, el, "the rebuilt node gets the forced focus");
    assert.equal(app.a11y.restoreFocus, false);
    doc.hasFocus = () => true;

    // A synthetic keydown without `key` (autofill) passes through all three key paths.
    const keyless = mods => Object.assign(new Event("keydown", {cancelable: true}), {keyCode: 0, ...mods});
    for (const mods of [{}, {ctrlKey: true}, {ctrlKey: true, altKey: true}]) {
        const label = "keydown without key " + JSON.stringify(mods);
        for (const [target, prevented] of [[ime, !!mods.ctrlKey], [canvas, true]]) {
            messages.length = 0;
            assert.equal(fire(target, "keydown", {keyCode: 0, ...mods}).defaultPrevented, prevented, label);
            assert.deepEqual(messages.map(([type]) => type), ["ToWasmKeyDown"], label);
        }
        messages.length = 0;
        app.a11y.key(3n, keyless(mods), true);
        assert.equal(messages.length, 0, label + " in a semantic input stays with the browser");
    }

    // Writing the app's selection back is not the user's selection, also outside apply():
    // after a frame (dirty text) and after a refused edit.
    const userSelects = at => { el.selectionStart = el.selectionEnd = at; messages.length = 0; fire(el, "select"); };
    const resyncs = {
        "after a frame": () => { app.a11y.dirtyText.add(3n); app.a11y.afterFrame(); },
        "after a refused edit": () => { app.a11y.pendingEdits.set(9n, 3n); app.a11y.actionDone(9n, 2); },
    };
    for (const [when, resync] of Object.entries(resyncs)) {
        userSelects(3);
        assert.deepEqual(actions(), [[4, {tag: 3, start: 3, end: 3}]], "the user's selection is sent");
        messages.length = 0;
        resync();
        assert.equal(el.selectionStart, 0, "the app's selection is written back " + when);
        assert.deepEqual([messages.length, app.a11y.syncing], [0, false], "a text sync " + when + " sends nothing back");
    }
    app.a11y.syncing = true;
    app.a11y.syncNodeText(3n);
    assert.equal(app.a11y.syncing, true, "a text sync inside another sync leaves that one on");
});

test("mobile_renderstack_keyboard_never_focuses_dom_textarea_or_ime_input", () => {
    for (const a11y of [true, false]) {
        const label = a11y ? "with the mirror" : "without it";
        const {app, doc, canvas, messages, update, semanticField} = browser({}, {renderstack: true, a11y});
        assert.ok(!app.ime_input, "no IME textarea " + label);
        assert.equal(app.text_area, undefined, "no legacy textarea " + label);
        app.bind_keyboard();
        app.ensure_ime_input();
        app.a11y.setEnabled?.(!a11y);
        app.a11y.setEnabled?.(a11y);
        assert.ok(!app.ime_input, "a mirror switched off and on creates none either " + label);
        assert.ok(!app.text_area, label);
        messages.length = 0;
        app.FromWasmShowTextIME({x: 4, y: 8});
        app.FromWasmHideTextIME();
        assert.deepEqual(messages, [], "show and hide are the in-app keyboard's: nothing reaches the DOM " + label);
        if (!a11y) {
            app.key_focus_takes_text = true;
            app.focus_keyboard_input(true, {x: 4, y: 8});
            assert.equal(doc.activeElement, canvas, "a tap focuses the canvas");
            continue;
        }
        // The semantic mirror of a text field describes it and never takes text.
        const field = semanticField();
        app.a11y.attributes(app.a11y.nodes.get(3n), field, null);
        assert.equal(field.readOnly, true, "the mirror's input is read-only");
        assert.equal(field.getAttribute("inputmode"), "none", "and asks for no browser keyboard");
        assert.equal(field.style.pointerEvents, "none", "taps go through to the canvas");
        app.key_focus_takes_text = true;
        update(3n);
        assert.equal(app.a11y.targetFocusElement(), canvas, "a focused text field keeps the canvas as the target");
        app.a11y.focusKeyboard(true, {x: 4, y: 8});
        app.a11y.syncFocus(true);
        assert.equal(doc.activeElement, canvas);
        assert.equal(field.focusCount, 0, "the text field's mirror is never focused");
        assert.equal(app.text_area, null);
    }
});

test("mobile_renderstack_keyboard_keeps_canvas_focus_on_touch_in_oopif", () => {
    const {app, doc, canvas, update, semanticField} = browser({}, {renderstack: true});
    const field = semanticField();
    const a = touch(25, 38);
    // In a sandboxed iframe the frame has no system focus until a tap gives it some: the tap's
    // focus goes to the canvas, which is what brings the frame its keys.
    doc.hasFocus = () => false;
    doc.activeElement = doc.body;
    app.onPump = () => {
        app.FromWasmKeyFocusTakesText({takes_text: true});
        update(3n);
    };
    sendTouch(canvas, "touchstart", [a], [a]);
    sendTouch(canvas, "touchend", [a], []);
    assert.equal(doc.activeElement, canvas, "the tap focuses the canvas, not the field's mirror");
    assert.equal(field.focusCount, 0);
    doc.hasFocus = () => true;
    for (const gesture of ["drag", "tap"]) {
        sendTouch(canvas, "touchstart", [a], [a]);
        if (gesture === "drag") sendTouch(canvas, "touchmove", [touch(60, 90)], [touch(60, 90)]);
        sendTouch(canvas, "touchend", [gesture === "drag" ? touch(60, 90) : a], []);
        update(3n);
        assert.equal(doc.activeElement, canvas, gesture + ": the canvas keeps the focus");
        assert.equal(field.focusCount, 0, gesture);
    }
});

test("mobile_hardware_keyboard_on_canvas_emits_physical_keyboard_and_text_input", () => {
    for (const a11y of [true, false]) {
        const label = a11y ? " (mirror on)" : " (mirror off)";
        const {app, canvas, messages} = browser({}, {renderstack: true, a11y});
        const key = (type, key, keyCode, mods = {}) => fire(canvas, type, {key, keyCode, ...mods});
        const sent = () => messages.map(([type, args]) => [type, type === "ToWasmTextInput" ? args.input
            : type === "ToWasmPhysicalKeyboard" ? args.connected : args.key.key_code]);
        app.key_focus_takes_text = true;
        assert.ok(key("keydown", "h", 72).defaultPrevented, "a typed character is the app's" + label);
        key("keyup", "h", 72);
        assert.deepEqual(sent(), [["ToWasmPhysicalKeyboard", true], ["ToWasmKeyDown", 72], ["ToWasmTextInput", "h"],
            ["ToWasmKeyUp", 72]], "the first real key says a keyboard is there, then types" + label);
        messages.length = 0;
        key("keydown", "I", 73, {shiftKey: true});
        key("keydown", "é", 69);
        key("keydown", "😀", 0);
        key("keydown", "Backspace", 8);
        assert.deepEqual(sent(), [["ToWasmKeyDown", 73], ["ToWasmTextInput", "I"], ["ToWasmKeyDown", 69],
            ["ToWasmTextInput", "é"], ["ToWasmKeyDown", 0], ["ToWasmTextInput", "😀"], ["ToWasmKeyDown", 8]],
            "once only; a named key types no text" + label);
        messages.length = 0;
        assert.equal(key("keydown", "v", 86, {metaKey: true}).defaultPrevented, false, "a paste chord stays the browser's" + label);
        key("keydown", "a", 65, {ctrlKey: true});
        key("keydown", "Unidentified", 229);
        key("keydown", "a", 65, {isComposing: true});
        assert.deepEqual(sent().filter(([type]) => type !== "ToWasmKeyDown"), [], "shortcuts and IME keys type nothing" + label);
        app.key_focus_takes_text = false;
        messages.length = 0;
        key("keydown", "j", 74);
        assert.deepEqual(sent(), [["ToWasmKeyDown", 74]], "a widget that takes no text gets the key alone" + label);
        // A finger on the screen: the next real key reports the keyboard again (the app may
        // have brought the soft one back for a tapped field).
        sendTouch(canvas, "touchstart", [touch(5, 5)], [touch(5, 5)]);
        sendTouch(canvas, "touchend", [touch(5, 5)], []);
        messages.length = 0;
        key("keydown", "k", 75);
        assert.deepEqual(sent()[0], ["ToWasmPhysicalKeyboard", true], label);
    }
});

test("desktop_a11y_keyboard_path_is_unchanged", () => {
    const {app, doc, canvas, messages, ime, semanticField, update} = browser();
    assert.ok(ime, "the desktop keeps its IME textarea");
    const field = semanticField();
    app.a11y.attributes(app.a11y.nodes.get(3n), field, null);
    assert.equal(field.readOnly, false, "the mirror's input takes text");
    assert.equal(field.getAttribute("inputmode"), null);
    app.key_focus_takes_text = true;
    update(3n);
    assert.equal(app.a11y.targetFocusElement(), field, "a text field's mirror is the focus target");
    app.a11y.focusKeyboard(true, {x: 4, y: 8});
    assert.equal(doc.activeElement, field);
    canvas.focus();
    messages.length = 0;
    fire(canvas, "keydown", {key: "h", keyCode: 72});
    assert.deepEqual(messages.map(([type]) => type), ["ToWasmKeyDown"], "no keyboard report, no text from the key");
    app.FromWasmShowTextIME({x: 4, y: 8});
    update(0n);
    app.FromWasmShowTextIME({x: 4, y: 8});
    assert.deepEqual([ime.style.left, ime.style.top], ["24px", "38px"], "the IME textarea follows the caret");
});

// Enter and Space activate the focused control. On a node that is no control (a window, a
// container) and on any node while the pointer is locked (a game's jump) they are the app's keys.
test("enter_and_space_activate_a_control_and_otherwise_reach_the_app", () => {
    const {app, doc, canvas, messages} = browser();
    const mirror = (id, role, actions) => {
        const node = {id, role, states: 0n, actions, bounds: {x: 0, y: 0, w: 70, h: 40}, children: [], relations: []};
        app.a11y.nodes.set(id, node);
        return app.a11y.layer.appendChild(app.a11y.create(node));
    };
    const button = mirror(5n, 2, 8), window_root = mirror(6n, 0, 0);
    assert.equal(button.tagName, "BUTTON");
    const type = (el, key, keyCode) => {
        messages.length = 0;
        const prevented = fire(el, "keydown", {key, keyCode}).defaultPrevented;
        fire(el, "keyup", {key, keyCode});
        return {prevented, sent: messages.map(([type, args]) => type === "ToWasmA11yAction"
            ? [type, args.bytes[1], args.bytes[2]] : [type, args.key.key_code])};
    };
    for (const [key, code] of [[" ", 32], ["Enter", 13]]) {
        const keys = [["ToWasmKeyDown", code], ["ToWasmKeyUp", code]];
        assert.deepEqual(type(button, key, code), {prevented: true, sent: [["ToWasmA11yAction", 5n, 8]]},
            `${JSON.stringify(key)} presses a button, once`);
        assert.deepEqual(type(window_root, key, code).sent, keys, `${JSON.stringify(key)} on a window reaches the app`);
        doc.pointerLockElement = canvas;
        assert.deepEqual(type(button, key, code).sent, keys, `${JSON.stringify(key)} under a pointer lock reaches the app`);
        assert.deepEqual(type(window_root, key, code).sent, keys);
        doc.pointerLockElement = null;
    }
    // A key that went down to the app comes up there, also when the lock ended between.
    doc.pointerLockElement = canvas;
    messages.length = 0;
    fire(button, "keydown", {key: " ", keyCode: 32});
    doc.pointerLockElement = null;
    fire(button, "keyup", {key: " ", keyCode: 32});
    assert.deepEqual(messages.map(([type, args]) => [type, args.key?.key_code]), [["ToWasmKeyDown", 32], ["ToWasmKeyUp", 32]]);
});

test("renderstack_keyboard_detection_by_pointer_platform_and_page_override", () => {
    const {makepad_use_renderstack_keyboard: detect} = load(class {}, new EventTarget(), {}, {}, {}, {search: ""}, class {});
    const win = (coarse, any_fine, extra = {}) => ({
        matchMedia: query => ({matches: query === "(pointer: coarse)" ? coarse : query === "(any-pointer: fine)" ? any_fine : false}),
        ...extra,
    });
    const phone = {userAgent: "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X)", maxTouchPoints: 5};
    const ipad = {userAgent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)", platform: "MacIntel", maxTouchPoints: 5};
    const mac = {userAgent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)", platform: "MacIntel", maxTouchPoints: 0};
    const touch_laptop = {userAgent: "Mozilla/5.0 (Windows NT 10.0)", platform: "Win32", maxTouchPoints: 10};
    assert.equal(detect(win(true, false), phone, ""), true, "a phone");
    assert.equal(detect(win(false, true), ipad, ""), true, "an iPad that says it is a Mac, also with a trackpad");
    assert.equal(detect(win(false, true), mac, ""), false, "a Mac");
    assert.equal(detect(win(false, true), touch_laptop, ""), false, "a touch laptop with a trackpad");
    assert.equal(detect(win(true, false), touch_laptop, ""), true, "a touch-only screen");
    assert.equal(detect(win(false, true), mac, "?vkbd=1"), true, "?vkbd=1 tries it on a desktop");
    assert.equal(detect(win(true, false), phone, "?a=1&vkbd=0"), false, "?vkbd=0 turns it off");
    assert.equal(detect(win(false, true, {makepadVirtualKeyboard: true}), mac, ""), true, "the page's flag");
    assert.equal(detect(win(true, false, {makepadVirtualKeyboard: false}), phone, ""), false);
    assert.equal(detect({}, {}, ""), false, "no media queries, no touch: a desktop");
    // iPadOS and a folding Apple device say "Macintosh" and may leave the deprecated platform empty.
    const fold = {userAgent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15", platform: "", maxTouchPoints: 5};
    assert.equal(detect(win(false, true), fold, ""), true, "a fold with an empty platform, also with a trackpad");
    assert.equal(detect(win(false, true), {...fold, platform: undefined}), true, "or none at all");
    assert.equal(detect(win(false, true), {...fold, maxTouchPoints: 1}, ""), false, "one touch point is no touch screen");
    assert.equal(detect(win(false, true), {...mac, platform: ""}, ""), false, "a Mac");
});

test("ipados_and_fold_safari_count_as_mobile_safari_by_user_agent", () => {
    const {makepad_is_touch_mac: is_touch_mac} = load(class {}, new EventTarget(), {}, {}, {}, {search: ""}, class {});
    const ua = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)";
    assert.equal(is_touch_mac({userAgent: ua, platform: "", maxTouchPoints: 5}), true);
    assert.equal(is_touch_mac({userAgent: "", platform: "MacIntel", maxTouchPoints: 5}), true);
    assert.equal(is_touch_mac({userAgent: ua, platform: "MacIntel", maxTouchPoints: 0}), false);
    assert.equal(is_touch_mac({userAgent: "Mozilla/5.0 (Windows NT 10.0)", maxTouchPoints: 10}), false);
    const nav = {userAgent: ua, platform: "", maxTouchPoints: 5};
    const {app, win} = browser(nav, {renderstack: true});
    win.navigator = nav;
    app.init_detection();
    assert.equal(app.detect.is_mobile_safari, true, "the DOM textarea path stays off");
    assert.equal(app.use_renderstack_keyboard, true);
});

test("renderstack_keyboard_seals_every_semantic_text_input", () => {
    const {app, doc, canvas, update, textNode} = browser({}, {renderstack: true});
    // A mirror is sealed from its creation, before anything describes it.
    const node = textNode(1 | 2);
    const field = app.a11y.create(node);
    assert.equal(field.tagName, "TEXTAREA");
    assert.deepEqual([field.readOnly, field.tabIndex, field.getAttribute("inputmode")], [true, -1, "none"]);
    app.a11y.layer.appendChild(field);
    app.a11y.elements.set(3n, field);
    app.a11y.nodes.set(3n, {...node, states: node.states | 1n << 8n});
    app.msg_class.a11y.states.focusable = 1n << 8n;
    app.a11y.attributes(app.a11y.nodes.get(3n), field, null);
    assert.equal(field.tabIndex, -1, "a focusable field is no tab stop: the canvas keeps the focus");
    assert.equal(field.readOnly, true);
    app.key_focus_takes_text = true;
    update(3n);
    // A screen reader or the page focusing the mirror anyway still makes no text input of it.
    field.focus();
    assert.equal(app.text_area, null, "a focused mirror is not the text area");
    app.a11y.suppressTextFocus = true;
    canvas.focus();
    app.a11y.syncFocus(true);
    assert.equal(app.text_area, null);
    app.a11y.focusKeyboard(true, {x: 4, y: 8});
    assert.equal(app.text_area, null);
    // No IME textarea exists with the in-app keyboard; one put there is never focused for text.
    const stray = app.ime_input = doc.createElement("textarea");
    app.a11y.restoreFocus = true;
    app.a11y.onKeyFocusTakesText(true);
    assert.equal(stray.focusCount, 0, "taking text focuses no DOM input");
    assert.equal(doc.activeElement, canvas);
});

test("fold_posture_and_viewport_segments_are_probed_relative_to_the_canvas", () => {
    const {makepad_measure_fold: measure} = load(class {}, new EventTarget(), {}, {}, {}, {search: ""}, class {});
    const canvas = {left: 0, top: 0, width: 800, height: 800};
    const media = matches => ({matchMedia: query => ({matches: matches.includes(query)})});
    const halves = [{x: 0, y: 0, width: 800, height: 400}, {x: 0, y: 420, width: 800, height: 380}];
    const none = {posture_folded: false, posture_api_available: false, viewport_segments: []};
    assert.deepEqual(measure({}, {}, canvas), none, "a browser without either API");
    assert.deepEqual(measure({viewport: {segments: halves}}, {devicePosture: {type: "folded"}}, canvas),
        {posture_folded: true, posture_api_available: true, viewport_segments: halves}, "Safari 27.1, tabletop");
    assert.deepEqual(measure({viewport: {segments: [halves[0]]}}, {devicePosture: {type: "continuous"}}, canvas),
        {posture_folded: false, posture_api_available: true, viewport_segments: []}, "one segment is one piece");
    assert.deepEqual(measure(media(["(device-posture: folded)"]), {}, canvas),
        {posture_folded: true, posture_api_available: true, viewport_segments: []}, "the posture by media query alone");
    assert.deepEqual(measure(media(["(device-posture: continuous)"]), {}, canvas).posture_api_available, true);
    // Without `window.viewport.segments`, CSS env() gives the segments the media queries count.
    const asked = [];
    const env = (column, row) => {
        asked.push([column, row]);
        return row ? {x: 0, y: 420, width: 800, height: 380} : column ? {x: 420, y: 0, width: 380, height: 800}
            : {x: 0, y: 0, width: 800, height: 400};
    };
    assert.deepEqual(measure(media(["(vertical-viewport-segments: 2)"]), {}, canvas, env).viewport_segments, halves);
    assert.deepEqual(asked, [[0, 0], [0, 1]], "one above the other");
    asked.length = 0;
    assert.equal(measure(media(["(horizontal-viewport-segments: 2)"]), {}, canvas, env).viewport_segments.length, 2);
    assert.deepEqual(asked, [[0, 0], [1, 0]], "side by side");
    assert.deepEqual(measure(media([]), {}, canvas, env).viewport_segments, [], "no split, no probe");
    // A canvas inside the page: its own coordinates, clipped to it; a fold that misses it is no split.
    const inset = {left: 20, top: 30, width: 300, height: 600};
    assert.deepEqual(measure({viewport: {segments: halves}}, {}, inset).viewport_segments,
        [{x: 0, y: 0, width: 300, height: 370}, {x: 0, y: 390, width: 300, height: 210}]);
    assert.deepEqual(measure({viewport: {segments: halves}}, {}, {...inset, height: 300}).viewport_segments, []);
    assert.deepEqual(measure({viewport: {segments: [halves[0], {x: 0, y: NaN, width: 800, height: 380}]}}, {}, canvas)
        .viewport_segments, [], "a segment that is no number");
    // A host's fold takes the place of the browser's own, clipped to the canvas the same way.
    const split = {posture_folded: true, posture_api_available: false,
        viewport_segments: [{x: 0, y: 0, width: 800, height: 400}, {x: 0, y: 400, width: 800, height: 400}]};
    assert.deepEqual(measure({viewport: {segments: [halves[0]]}}, {devicePosture: {type: "continuous"}}, inset, undefined, split),
        {posture_folded: true, posture_api_available: false,
            viewport_segments: [{x: 0, y: 0, width: 300, height: 370}, {x: 0, y: 370, width: 300, height: 230}]});
    assert.deepEqual(measure({viewport: {segments: halves}}, {devicePosture: {type: "folded"}}, canvas, undefined,
        {posture_folded: false, posture_api_available: true, viewport_segments: []}),
        {posture_folded: false, posture_api_available: true, viewport_segments: []}, "a host's flat screen too");
});

test("a_fold_reaches_the_app_in_its_window_info_and_a_posture_change_resends_it", () => {
    const posture = Object.assign(new EventTarget(), {type: "continuous"});
    const {app, win, messages} = browser({devicePosture: posture}, {renderstack: true});
    const queries = new Map();
    Object.assign(win, {
        requestAnimationFrame: () => 1,
        matchMedia: query => {
            if (!queries.has(query)) queries.set(query, Object.assign(new EventTarget(), {matches: false}));
            return queries.get(query);
        },
    });
    Object.assign(app, {render_quality: {pixel_budget: Infinity, dpr_ceiling: Infinity}, window_info: {},
        detect: {is_add_to_homescreen_safari: false}});
    app.update_window_info();
    assert.deepEqual([app.window_info.posture_folded, app.window_info.posture_api_available, app.window_info.viewport_segments],
        [false, true, []]);
    app.bind_screen_resize();
    assert.deepEqual([...queries.keys()].filter(q => q.includes("segments") || q === "(device-posture: folded)").length, 3,
        "it listens to the fold's media queries");
    // The canvas is 300 x 200 at (20, 30); the fold crosses it 100 px down the page.
    win.viewport = {segments: [{x: 0, y: 0, width: 400, height: 130}, {x: 0, y: 150, width: 400, height: 250}]};
    posture.type = "folded";
    messages.length = 0;
    posture.dispatchEvent(new Event("change"));
    const sent = messages.filter(([type]) => type === "ToWasmResizeWindow");
    assert.equal(sent.length, 1, "a bend resends the window info once");
    assert.deepEqual([sent[0][1].window_info.posture_folded, sent[0][1].window_info.viewport_segments],
        [true, [{x: 0, y: 0, width: 300, height: 100}, {x: 0, y: 120, width: 300, height: 80}]]);
    win.viewport = {segments: null};
    queries.get("(vertical-viewport-segments: 2)").dispatchEvent(new Event("change"));
    assert.deepEqual(messages.filter(([type]) => type === "ToWasmResizeWindow").at(-1)[1].window_info.viewport_segments, [],
        "a segment query's change measures again");
    // The host page's fold for this frame reaches the app at once, a repeat sends nothing, and
    // null hands the frame its own measure back.
    const resizes = () => messages.filter(([type]) => type === "ToWasmResizeWindow");
    const before = resizes().length;
    const split = {posture_folded: true, posture_api_available: false, viewport_segments: [
        {x: 0, y: 0, width: 400, height: 130}, {x: 0, y: 130, width: 400, height: 270}, ]};
    app.set_external_fold(split);
    app.set_external_fold(JSON.parse(JSON.stringify(split)));
    assert.equal(resizes().length, before + 1, "one resend for one change");
    assert.deepEqual([resizes().at(-1)[1].window_info.posture_folded, resizes().at(-1)[1].window_info.viewport_segments],
        [true, [{x: 0, y: 0, width: 300, height: 100}, {x: 0, y: 100, width: 300, height: 100}]]);
    app.set_external_fold(null);
    assert.deepEqual([resizes().length, resizes().at(-1)[1].window_info.posture_folded], [before + 2, true],
        "the browser's own folded posture again");
    assert.deepEqual(resizes().at(-1)[1].window_info.viewport_segments, []);
});

test("display_rotation_helpers_turn_the_picture_clockwise_and_compose_to_identity", () => {
    const {makepad_normalize_display_rotation: normalize, makepad_rotate_safe_area_insets: rotate_insets,
        makepad_physical_to_logical_point: to_logical, makepad_logical_to_physical_point: to_physical,
        makepad_physical_to_logical_delta: to_logical_delta, makepad_turn_rect: turn_rect,
    } = load(class {}, new EventTarget(), {}, {}, {}, {search: ""}, class {});
    assert.deepEqual([0, 90, 180, 270, -90, -180, -270, -360, 360, 450, 44, 45, -45, -135, "90", null, undefined, NaN, Infinity, "x"]
        .map(normalize), [0, 90, 180, 270, 270, 180, 90, 0, 0, 90, 0, 90, 0, 270, 90, 0, 0, 0, 0, 0]);
    // A 300 x 200 canvas; turned a quarter, the picture is 200 x 300.
    const [W, H] = [300, 200];
    const picture = deg => deg % 180 ? [H, W] : [W, H];
    // The picture's top-left and top-right on the canvas: a clockwise turn, corner by corner.
    const top_corners = {0: [[0, 0], [W, 0]], 90: [[W, 0], [W, H]], 180: [[W, H], [0, H]], 270: [[0, H], [0, 0]]};
    // The canvas point (50, 40) in the picture, as the spec writes it.
    const at = {0: [50, 40], 90: [40, W - 50], 180: [W - 50, H - 40], 270: [H - 40, 50]};
    for (const deg of [0, 90, 180, 270]) {
        const [pw] = picture(deg);
        const corners = [to_physical(0, 0, W, H, deg), to_physical(pw, 0, W, H, deg)].map(({x, y}) => [x, y]);
        assert.deepEqual(corners, top_corners[deg], `${deg}: the picture's top edge`);
        const p = to_logical(50, 40, W, H, deg);
        assert.deepEqual([p.x, p.y], at[deg], `${deg}: a canvas point`);
        for (const [x, y] of [[0, 0], [W, H], [50, 40], [299.5, 0.25], [12, 187]]) {
            const l = to_logical(x, y, W, H, deg), back = to_physical(l.x, l.y, W, H, deg);
            assert.deepEqual([back.x, back.y], [x, y], `${deg}: physical -> logical -> physical`);
            const q = to_physical(x % H, y % H, W, H, deg), again = to_logical(q.x, q.y, W, H, deg);
            assert.deepEqual([again.x, again.y], [x % H, y % H], `${deg}: logical -> physical -> logical`);
            // A movement turns as the points at its ends do.
            const d = to_logical_delta(3, -8, deg), end = to_logical(x + 3, y - 8, W, H, deg);
            assert.deepEqual([d.x, d.y], [end.x - l.x, end.y - l.y], `${deg}: a delta`);
        }
    }
    // The canvas's safe area as the picture's, edge by edge.
    const insets = {top: 1, right: 2, bottom: 3, left: 4};
    assert.deepEqual([0, 90, 180, 270, -90].map(deg => rotate_insets(insets, deg)), [
        {top: 1, right: 2, bottom: 3, left: 4},
        {top: 2, right: 3, bottom: 4, left: 1},
        {top: 3, right: 4, bottom: 1, left: 2},
        {top: 4, right: 1, bottom: 2, left: 3},
        {top: 4, right: 1, bottom: 2, left: 3},
    ]);
    // At 90 the picture's top edge is the canvas's right edge, which is where its top inset came from.
    assert.equal(to_physical(10, 0, W, H, 90).x, W);
    assert.equal(to_physical(10, 0, W, H, 270).x, 0);
    // A fold's band across the canvas's top, turned a quarter, is the picture's left band.
    const map = deg => (x, y) => to_logical(x, y, W, H, deg);
    assert.deepEqual(turn_rect({x: 0, y: 0, width: W, height: 90}, map(90)), {x: 0, y: 0, width: 90, height: W});
    assert.deepEqual(turn_rect({x: 0, y: 0, width: W, height: 90}, map(270)), {x: H - 90, y: 0, width: 90, height: W});
    assert.deepEqual(turn_rect({x: 10, y: 20, width: 30, height: 40}, map(180)), {x: W - 40, y: H - 60, width: 30, height: 40});
});

test("display_rotation_turns_window_info_and_every_pointer_while_the_canvas_keeps_its_size", () => {
    const {app, win, messages, canvas} = browser();
    Object.assign(win, {requestAnimationFrame: () => 1});
    // The canvas is 300 x 200 CSS px at (20, 30) on the page, at DPR 1.
    Object.assign(app, {render_quality: {pixel_budget: Infinity, dpr_ceiling: Infinity}, window_info: {},
        detect: {is_add_to_homescreen_safari: false, is_firefox: true},
        external_safe_area_insets: {top: 47, right: 5, bottom: 34, left: 21}});
    app.update_window_info();
    app.bind_screen_resize();
    const info = () => ({...app.window_info});
    const upright = info();
    assert.deepEqual([upright.display_rotation, upright.inner_width, upright.inner_height, canvas.width, canvas.height],
        [0, 300, 200, 300, 200]);
    // The canvas's own safe area: (47, 21) less its place on the page.
    const safe = i => [i.safe_top, i.safe_right, i.safe_bottom, i.safe_left];
    assert.deepEqual(safe(upright), [17, 5, 34, 1]);
    const sent = type => messages.filter(([t]) => t === type).map(([, args]) => args);
    const page = {x: 70, y: 70}; // (50, 40) on the canvas
    const turns = {
        0: {size: [300, 200], safe: [17, 5, 34, 1], at: [70, 70], wheel: [3, -8], radii: [3, 7]},
        90: {size: [200, 300], safe: [5, 34, 1, 17], at: [20 + 40, 30 + 250], wheel: [-8, -3], radii: [7, 3]},
        180: {size: [300, 200], safe: [34, 1, 17, 5], at: [20 + 250, 30 + 160], wheel: [-3, 8], radii: [3, 7]},
        270: {size: [200, 300], safe: [1, 17, 5, 34], at: [20 + 160, 30 + 50], wheel: [8, 3], radii: [7, 3]},
    };
    for (const deg of [90, 180, 270, 0]) {
        const want = turns[deg];
        const resizes = sent("ToWasmResizeWindow").length;
        app.set_display_rotation(deg);
        const now = info();
        assert.equal(sent("ToWasmResizeWindow").length, resizes + 1, `${deg}: the app hears the turn at once`);
        assert.deepEqual([now.display_rotation, now.inner_width, now.inner_height], [deg, ...want.size], `${deg}: size`);
        assert.deepEqual(safe(now), want.safe, `${deg}: safe area`);
        assert.deepEqual([canvas.width, canvas.height, now.dpi_factor], [300, 200, 1], `${deg}: the canvas keeps its pixels`);

        messages.length = 0;
        fire(canvas, "mousedown", {pageX: page.x, pageY: page.y, clientX: page.x, clientY: page.y, button: 0, buttons: 1});
        fire(win, "mouseup", {pageX: page.x, pageY: page.y, clientX: page.x, clientY: page.y, button: 0, buttons: 0});
        const [down] = sent("ToWasmMouseDown"), [up] = sent("ToWasmMouseUp");
        assert.deepEqual([down.mouse.x, down.mouse.y, up.mouse.x, up.mouse.y], [...want.at, ...want.at], `${deg}: mouse`);
        const back = app.logical_to_page_point(down.mouse.x, down.mouse.y);
        assert.deepEqual([back.x, back.y], [page.x, page.y], `${deg}: the app's point is where the pointer was`);

        const finger = {identifier: 4, pageX: page.x, pageY: page.y, clientX: page.x, clientY: page.y, radiusX: 3, radiusY: 7, rotationAngle: 15};
        fire(canvas, "touchstart", {changedTouches: [finger], touches: [finger]});
        fire(canvas, "touchend", {changedTouches: [finger], touches: []});
        for (const {touches: [t]} of sent("ToWasmTouchUpdate")) {
            assert.deepEqual([t.x, t.y, t.radius_x, t.radius_y, t.rotation_angle], [...want.at, ...want.radii, 15], `${deg}: touch`);
        }

        fire(canvas, "wheel", {pageX: page.x, pageY: page.y, deltaX: 3, deltaY: -8, deltaMode: 0});
        app.flush_coalesced_input();
        const [wheel] = sent("ToWasmScroll");
        assert.deepEqual([wheel.x, wheel.y, wheel.scroll_x, wheel.scroll_y], [...want.at, ...want.wheel], `${deg}: wheel`);

        // A locked pointer stays at the lock point; its movement turns with the picture.
        app.pointer_lock_point = {x: page.x, y: page.y};
        fire(win, "mousemove", {pageX: 900, pageY: 900, movementX: 3, movementY: -8, buttons: 0});
        app.flush_coalesced_input();
        app.pointer_lock_point = null;
        const [locked] = sent("ToWasmMouseMove");
        assert.deepEqual([locked.mouse.x, locked.mouse.y, locked.dx, locked.dy], [...want.at, ...want.wheel], `${deg}: pointer lock`);

        // The app's caret goes back onto the canvas for the browser's IME.
        const caret = app.physical_to_logical_point(50, 40);
        app.update_ime_input_pos(caret);
        assert.deepEqual([app.ime_input.style.left, app.ime_input.style.top], ["70px", "70px"], `${deg}: IME`);
        // The accessibility mirror is the picture, turned onto the canvas with it.
        const layer = app.a11y.layer.style;
        assert.deepEqual([layer.width, layer.height], want.size.map(v => `${v}px`), `${deg}: mirror size`);
        assert.equal(layer.transform, {0: "", 90: "translate(300px, 0px) rotate(90deg)",
            180: "translate(300px, 200px) rotate(180deg)", 270: "translate(0px, 200px) rotate(270deg)"}[deg]);
    }
    // The same turn again, or one that normalises to it, sends nothing; -90 is 270.
    const resizes = sent("ToWasmResizeWindow").length;
    app.set_display_rotation(0);
    app.set_display_rotation(-360);
    assert.equal(sent("ToWasmResizeWindow").length, resizes);
    app.set_display_rotation(-90);
    assert.deepEqual([app.display_rotation, info().display_rotation, info().inner_width], [270, 270, 200]);
});
