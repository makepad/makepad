// Node-only logic rig. No browser, layout engine, GPU, packages or permission prompts.
// Run from the repository root: node tools/a11y_rigs/web_logic.mjs
import assert from "node:assert/strict";
import {readFileSync} from "node:fs";
const source = readFileSync(new URL("../../platform/src/os/web/a11y.js", import.meta.url), "utf8");
const {MakepadA11y} = await import(`data:text/javascript;base64,${Buffer.from(source).toString("base64")}`);

// Minimal DOM double: models focus, nesting and selection, but makes no claim about browser AX or pixels.
class Element {
    constructor(tag) {
        this.tagName = tag.toUpperCase(); this.children = []; this.attributes = new Map();
        this.dataset = {}; this.events = new Map(); this.writes = 0;
        this.style = new Proxy({}, {set: (o, k, v) => { this.writes++; o[k] = v; return true; }});
        this.value = ""; this.selectionStart = 0; this.selectionEnd = 0; this.selectionDirection = "none";
        this.text = ""; this.tabIndex = -1;
    }
    appendChild(el) { this.insertBefore(el, null); return el; }
    append(...els) { for (const el of els) this.appendChild(el); }
    insertBefore(el, next) {
        el.remove(); const i = next ? this.children.indexOf(next) : this.children.length;
        assert.ok(i >= 0); this.children.splice(i, 0, el); el.parentElement = this;
    }
    remove() {
        if (this.parentElement) {
            if (this.contains(document.activeElement)) document.activeElement = document.body;
            const parent = this.parentElement; parent.children.splice(parent.children.indexOf(this), 1);
            this.parentElement = null;
        }
    }
    replaceWith(el) { this.parentElement.insertBefore(el, this); this.remove(); }
    replaceChildren(...els) { for (const child of [...this.children]) child.remove(); this.text = ""; this.append(...els); }
    set textContent(text) { this.replaceChildren(); this.text = text; }
    get textContent() { return this.text + this.children.map(el => el.textContent).join(""); }
    get firstElementChild() { return this.children[0] || null; }
    get nextElementSibling() { return this.parentElement?.children[this.parentElement.children.indexOf(this) + 1] || null; }
    setAttribute(name, value) { this.writes++; this.attributes.set(name, String(value)); }
    getAttribute(name) { return this.attributes.get(name) ?? null; }
    hasAttribute(name) { return this.attributes.has(name); }
    removeAttribute(name) { this.writes++; this.attributes.delete(name); }
    addEventListener(name, callback) { this.events.set(name, callback); }
    focus() { document.activeElement = this; this.events.get("focus")?.(); }
    blur() { document.activeElement = document.body; }
    contains(el) { return el === this || this.children.some(child => child.contains(el)); }
    querySelectorAll() {
        return this.children.flatMap(el => [...(el.dataset.a11yId ? [el] : []), ...el.querySelectorAll()]);
    }
    setSelectionRange(a, b, direction) { this.selectionStart = a; this.selectionEnd = b; this.selectionDirection = direction; }
    getBoundingClientRect() {
        const parent = this.parentElement?.getBoundingClientRect() || {left: 0, top: 0};
        return {left: parent.left + (parseFloat(this.style.left) || 0), top: parent.top + (parseFloat(this.style.top) || 0),
            width: parseFloat(this.style.width) || 0, height: parseFloat(this.style.height) || 0};
    }
}
const documentEvents = new Map();
globalThis.document = {body: new Element("body"), createElement: tag => new Element(tag), hasFocus: () => true,
    addEventListener(name, callback) { documentEvents.set(name, callback); }};
globalThis.window = {scrollX: 0, scrollY: 0, addEventListener() {}};
globalThis.location = {search: ""};
globalThis.ResizeObserver = class {observe() {}};
globalThis.requestAnimationFrame = callback => callback();
const states = {focusable: 1n, focused: 2n, disabled: 4n, hidden: 8n, selected: 16n, selectable: 32n,
    expanded: 64n, collapsed: 128n, pressed: 256n, read_only: 512n, required: 1024n, busy: 2048n,
    modal: 4096n, multiselectable: 8192n, editable: 32768n, invalid: 262144n, has_popup: 524288n,
    multiline: 1048576n, protected: 2097152n, vertical: 4194304n, horizontal: 8388608n, submit_on_enter: 33554432n};
const actions = {focus: 1, press: 2, toggle: 4, increment: 32, decrement: 64, set_value: 128,
    select: 256, set_text_selection: 32768, replace_text: 65536};
const codec = {states, actions, roles: {0: "", 1: "application", 6: "button", 7: "button", 34: "slider", 40: "textbox", 41: "textbox", 44: ""},
    roleNames: {0: "generic", 1: "window", 6: "button", 7: "toggle_button", 34: "slider", 40: "text_field", 41: "text_area", 44: "static_text"},
    encodeAction: (req, id, action, arg) => ({req, id, action, arg})};
const sent = [], canvas = new Element("canvas");
Object.assign(canvas.style, {left: "20px", top: "30px", width: "800px", height: "600px"});
let pumps = 0;
const app = {canvas, msg_class: {a11y: codec}, to_wasm: {
    ToWasmA11yAction: message => sent.push(message.bytes), ToWasmA11yState: message => sent.push(message),
    ToWasmKeyDown: message => sent.push(message), ToWasmKeyUp: message => sent.push(message)},
    do_wasm_pump: () => pumps++, resume_audio_from_gesture() {}, bind_keyboard() { this.text_area = document.createElement("textarea"); document.body.appendChild(this.text_area); }};
const mirror = new MakepadA11y(app, true); app.a11y = mirror;
function node(id, fields = {}) {
    return {id: BigInt(id), role: 0, name: "", description: "", value: "", role_description: "", key_shortcut: "",
        placeholder: "", states: 0n, actions: 0, bounds: {x: 0, y: 0, w: 100, h: 100}, range: null,
        toggle: 0, level: 0, pos_in_set: 0, set_size: 0, live: 0, relations: {}, table: null,
        children: [], text: null, ...fields};
}
function apply(nodes, fields = {}) { mirror.apply(0, {full: false, root: 1n, focus: 2n, removed: [], notifications: [], nodes, ...fields}); }
const root = node(1, {role: 1, children: [2n, 3n, 4n, 5n]}), button = node(2, {
    role: 6, name: "Save", states: states.focusable, actions: actions.focus | actions.press,
    bounds: {x: 10, y: 20, w: 80, h: 24}});
const edit = node(3, {role: 40, name: "Name", states: states.focusable | states.editable,
    actions: actions.focus | actions.replace_text | actions.set_text_selection,
    text: {content: "hé🦀", selection: [7, 1]}, bounds: {x: 20, y: 60, w: 120, h: 24}});
const slider = node(4, {role: 34, name: "Level", states: states.focusable,
    actions: actions.focus | actions.increment | actions.decrement, range: {min: 0, max: 10, now: 5}});
const label = node(5, {role: 44, name: "Static text"});
apply([edit, button, slider, label, root], {full: true});
assert.match(mirror.selfCheck(), /PASS \(5 nodes\)/);
assert.equal(sent.length, 0, "tree focus must not echo a focus action");
assert.equal(document.activeElement, mirror.elements.get(2n));
assert.equal(mirror.elements.get(5n).textContent, "Static text");
assert.equal(mirror.elements.get(3n).selectionStart, 1);
assert.equal(mirror.elements.get(3n).selectionEnd, 4);
assert.equal(mirror.elements.get(3n).selectionDirection, "backward");
const buttonElement = mirror.elements.get(2n), before = buttonElement.writes;
apply([node(5, {role: 44, name: "Updated text"})]);
assert.equal(buttonElement.writes, before, "an unrelated diff must not write the button");
assert.equal(mirror.elements.get(2n), buttonElement);
assert.equal(document.activeElement, buttonElement);

// Reparenting, sibling order and geometry work independently of wire node order.
apply([node(6, {bounds: {x: 50, y: 10, w: 200, h: 100}, children: [2n]}), node(1, {role: 1, children: [6n, 3n, 4n, 5n]})]);
assert.equal(buttonElement.parentElement, mirror.elements.get(6n));
assert.equal(buttonElement.style.left, "-40px");
assert.match(mirror.selfCheck(), /PASS/);
apply([node(6, {bounds: {x: 60, y: 10, w: 200, h: 100}, children: [2n]})]);
assert.equal(buttonElement.style.left, "-50px");
assert.match(mirror.selfCheck(), /PASS/);
apply([node(1, {role: 1, children: [2n, 4n, 3n, 5n]})], {removed: [6n]});
assert.equal(buttonElement.parentElement, mirror.elements.get(1n));
assert.match(mirror.selfCheck(), /PASS/);

const key = (key, extra = {}) => ({key, keyCode: 0, charCode: 0, timeStamp: 0,
    repeat: false, preventDefault() { this.prevented = true; }, stopPropagation() {}, ...extra});
mirror.key(2n, key("Enter"), true);
mirror.key(2n, key("Enter"), false);
assert.equal(sent.pop().action, actions.press);
mirror.key(4n, key("ArrowRight"), true);
assert.equal(sent.pop().action, actions.increment);
const tab = key("Tab"); mirror.key(2n, tab, true); assert.equal(tab.prevented, undefined);
apply([node(2, {...button, states: states.focusable | states.disabled})]);
mirror.activate(2n); assert.equal(sent.length, 0);
assert.equal(buttonElement.tabIndex, -1);
assert.equal(buttonElement.getAttribute("aria-disabled"), "true");
apply([button]); assert.equal(buttonElement.getAttribute("aria-disabled"), null);

// Native input and composition yield one UTF-8 edit and a directional selection in one pump.
const input = mirror.elements.get(3n);
input.focus(); assert.equal(app.text_area, input); assert.equal(sent.pop().action, actions.focus);
apply([], {focus: 3n});
mirror.composing.add(3n);
input.value = "hé🦁"; input.setSelectionRange(4, 4, "none");
mirror.edit(3n); assert.equal(sent.length, 0);
mirror.composing.delete(3n); const oldPumps = pumps;
mirror.edit(3n);
assert.equal(pumps, oldPumps + 1);
assert.deepEqual(sent.shift().arg, {tag: 4, start: 3, end: 7, text: "🦁"});
assert.deepEqual(sent.shift().arg, {tag: 3, start: 7, end: 7});
mirror.edit(3n); assert.equal(sent.length, 0, "the final input event must not replay composition before the next frame");
apply([node(3, {...edit, text: {content: "hé🦁", selection: [7, 7]}})], {focus: 3n});
mirror.edit(3n); assert.equal(sent.length, 0, "compositionend followed by input must not duplicate the edit");
input.setSelectionRange(1, 4, "backward"); mirror.select(3n);
assert.deepEqual(sent.pop().arg, {tag: 3, start: 7, end: 1});
const backspace = key("Backspace"); mirror.key(3n, backspace, true);
assert.equal(sent.length, 0); assert.equal(backspace.prevented, undefined);

// Full replacement resets attributes and native control kind, removals disappear, disable releases IME.
apply([root, button, node(3, {...edit, states: states.focusable | states.editable | states.multiline}), slider, label], {full: true, focus: 3n});
assert.equal(mirror.elements.get(3n).tagName, "TEXTAREA");
assert.equal(app.text_area, mirror.elements.get(3n));
apply([node(1, {role: 1, children: [2n, 3n, 4n]})], {focus: 3n, removed: [5n], notifications: [{tag: 8, live: 1, text: "Saved"}]});
assert.equal(mirror.elements.has(5n), false);
assert.equal(mirror.live[1].textContent, "Saved");
mirror.setEnabled(false); assert.equal(mirror.nodes.size, 0); assert.equal(mirror.layer.hidden, true);
const fallback = app.text_area; assert.equal(fallback.tagName, "TEXTAREA");
mirror.setEnabled(true); assert.equal(app.text_area, null); assert.equal(fallback.parentElement, null);
assert.match(mirror.selfCheck(), /FAIL.*0 nodes/);
apply([root, button, edit, slider, label], {full: true, focus: 3n});
const originalInput = mirror.elements.get(3n);
apply([node(3, {...edit, states: states.focusable | states.editable | states.multiline})], {focus: 3n});
assert.notEqual(mirror.elements.get(3n), originalInput);
assert.equal(document.activeElement, mirror.elements.get(3n), "replacing the focused input must keep DOM focus");
apply([node(3, {...edit, role: 41})], {focus: 3n});
assert.equal(mirror.elements.get(3n).getAttribute("aria-multiline"), "true");
const enter = key("Enter"); mirror.key(3n, enter, true); assert.equal(enter.prevented, undefined);
const ime = app.ime_input = document.body.appendChild(new Element("textarea"));
app.key_focus_takes_text = false;
const pointInsideEdit = {x: 40, y: 70};

// oopif_focus_gesture_breaks_deadlock
apply([root, button, edit, slider, label], {full: true});
const field = mirror.elements.get(3n);
const beforeGesture = sent.length;
document.hasFocus = () => false;
app.key_focus_takes_text = true;
mirror.focusKeyboard(true, pointInsideEdit);
assert.equal(document.activeElement, field);
canvas.focus();
apply([], {focus: 3n});
assert.equal(document.activeElement, field, "gesture restores DOM focus before OOPIF focus acknowledgement");
assert.equal(sent.length, beforeGesture, "tree and gesture focus send no redundant action");
document.hasFocus = () => true;

// passive_apply_does_not_steal_external_focus
const external = document.body.appendChild(new Element("input"));
external.focus();
app.key_focus_takes_text = false;
apply([], {focus: 2n});
assert.equal(document.activeElement, external);
mirror.focusKeyboard(true);
assert.equal(document.activeElement, mirror.elements.get(2n));

// blur_to_canvas_not_body and non_semantic_text_editor_focuses_ime_input
apply([], {focus: 0n});
assert.equal(document.activeElement, canvas);
app.key_focus_takes_text = true;
mirror.onKeyFocusTakesText(true);
assert.equal(document.activeElement, ime);
canvas.focus();
mirror.syncFocus();
assert.equal(document.activeElement, ime);
app.key_focus_takes_text = false;
mirror.onKeyFocusTakesText(false);
assert.equal(document.activeElement, canvas);

// code_editor_non_editable_semantics_stays_raw
const code = node(7, {role: 41, states: states.focusable | states.editable, actions: actions.focus});
apply([node(1, {...root, children: [...root.children, 7n]}), code], {focus: 7n});
const codeElement = mirror.elements.get(7n);
assert.equal(codeElement.style.pointerEvents, "none");
assert.equal(mirror.isSemanticTextElement(codeElement), false);
app.key_focus_takes_text = true;
mirror.onKeyFocusTakesText(true);
assert.equal(document.activeElement, ime);
app.key_focus_takes_text = false;
apply([node(7, {...code, states: states.focusable | states.read_only})], {focus: 7n});
assert.equal(document.activeElement, codeElement);
const arrow = key("ArrowDown", {keyCode: 40});
mirror.key(7n, arrow, true);
assert.ok(arrow.prevented && sent.pop().key.key_code === 40);
mirror.key(7n, arrow, false);
sent.length = 0;

// multiline_enter_and_submit_on_enter
function textNode(multiline, submit, content = "") {
    return node(3, {...edit, states: edit.states | (multiline ? states.multiline : 0n)
        | (submit ? states.submit_on_enter : 0n), text: {content, selection: [0, 0]}});
}
app.key_focus_takes_text = true;
for (const [multiline, submit] of [[true, false], [true, true], [false, false]]) {
    apply([textNode(multiline, submit)], {focus: 3n});
    assert.equal(mirror.elements.get(3n).getAttribute("enterkeyhint"), submit ? "send" : null);
    for (const mods of [{}, {shiftKey: true}, {metaKey: true}, {ctrlKey: true}]) {
        const submits = !multiline || !!(mods.metaKey || mods.ctrlKey) || (submit && !mods.shiftKey);
        const down = key("Enter", {keyCode: 13, ...mods});
        mirror.key(3n, down, true);
        assert.equal(!!down.prevented, submits);
        assert.equal(sent.length, submits ? 1 : 0);
        if (submits) assert.equal(sent.pop().key.key_code, 13);
        mirror.key(3n, key("Enter", {keyCode: 13, ...mods, metaKey: false, ctrlKey: false}), false);
        assert.equal(sent.length, submits ? 1 : 0);
        if (submits) assert.equal(sent.pop().key.key_code, 13);
    }
}

// semantic_text_undo_and_clipboard_chords
for (const mods of [{metaKey: true}, {ctrlKey: true, shiftKey: true}]) {
    const undo = key("z", {keyCode: 90, ...mods});
    mirror.key(3n, undo, true);
    assert.ok(undo.prevented && sent.pop().key.key_code === 90);
    mirror.key(3n, undo, false);
    assert.equal(sent.pop().key.key_code, 90);
}
for (const letter of ["c", "x", "v"]) {
    const chord = key(letter, {keyCode: letter.toUpperCase().charCodeAt(0), metaKey: true});
    canvas.events.get("keydown")(chord);
    assert.equal(chord.prevented, undefined);
    canvas.events.get("keyup")(chord);
}
sent.length = 0;

// subframe_submit_and_rejected_edit_reconciliation
apply([textNode(true, true)], {focus: 3n});
const composer = mirror.elements.get(3n);
function typeInComposer(value) {
    composer.value = value;
    composer.setSelectionRange(value.length, value.length);
    mirror.edit(3n);
    const [replace, selection] = sent.splice(0);
    assert.equal(selection.action, actions.set_text_selection);
    return replace;
}
const first = typeInComposer("h");
mirror.actionDone(first.req, 0);
mirror.key(3n, key("Enter", {keyCode: 13}), true);
sent.length = 0;
apply([], {focus: 3n});
mirror.afterFrame();
assert.equal(composer.value, "");
assert.deepEqual(typeInComposer("w").arg, {tag: 4, start: 0, end: 0, text: "w"});
mirror.afterFrame();
const rejected = typeInComposer("a");
mirror.actionDone(rejected.req, 4);
assert.equal(composer.value, "");

// selectionchange_syncs_collapsed_caret
apply([textNode(true, true, "abcd")], {focus: 3n});
composer.setSelectionRange(2, 2);
documentEvents.get("selectionchange")();
assert.deepEqual(sent.pop().arg, {tag: 3, start: 2, end: 2});
documentEvents.get("selectionchange")();
assert.equal(sent.length, 0);

// touch_drag_suppresses_text_focus_until_tap
canvas.focus();
app.touch_active = true;
apply([], {focus: 0n});
mirror.onKeyFocusTakesText(true);
assert.equal(document.activeElement, canvas);
app.touch_active = false;
mirror.onTouchDragOrCancel();
for (const focus of [0n, 3n, 7n]) {
    if (focus === 7n) app.key_focus_takes_text = false;
    apply([], {focus});
    assert.equal(document.activeElement, canvas, "post-drag frame keeps focus off text targets");
}
app.key_focus_takes_text = true;
mirror.focusKeyboard(true);
assert.equal(document.activeElement, ime);
canvas.focus();
mirror.onTouchDragOrCancel();
mirror.rawKey(key("k", {keyCode: 75, metaKey: true}), true);
assert.equal(mirror.suppressTextFocus, false);
apply([], {focus: 3n});
mirror.onTouchDragOrCancel();
assert.equal(document.activeElement, composer, "a drag can preserve an already focused editor");
app.key_focus_takes_text = false;
mirror.onTouchDragOrCancel();
assert.equal(document.activeElement, canvas);
console.log("web mirror logic: PASS (tree, focus, touch, submission, clipboard keys, caret and edit reconciliation)");
