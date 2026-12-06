const harness = await import("makepad-web-test").catch(() => null);
const {test} = harness ?? await import("node:test");
const assert = harness?.assert ?? (await import("node:assert/strict")).default;
const read = harness?.read_text ?? (await import("node:fs")).readFileSync;
const source = read(new URL("./web.js", import.meta.url), "utf8")
    .replace(/^import .*\n/gm, "").replace(/^export /gm, "");
const load = new Function("WasmBridge", "window", "document", "console", source + "\nreturn WasmWebBrowser;");

test("canvas_setup_disables_browser_focus_outline_and_touch_gestures", () => {
    const WasmWebBrowser = load(class {}, new EventTarget(), {}, {});
    class TestBrowser extends WasmWebBrowser {
        wasm_create_app() { return 1; }
        create_js_message_bridge() {}
        init_detection() {}
        dispatch_first_msg() {}
    }
    const canvas = {style: {}};
    new TestBrowser({}, {}, canvas);
    assert.equal(canvas.style.outline, "none");
    assert.equal(canvas.style.touchAction, "none");
});

function fire(target, type, fields = {}) {
    target.dispatchEvent(Object.assign(new Event(type, {cancelable: true}), fields));
}

function browser() {
    const win = new EventTarget(), doc = new EventTarget(), canvas = new EventTarget();
    doc.body = {};
    doc.hidden = false;
    let frame;
    win.requestAnimationFrame = callback => { frame = callback; return 1; };
    const capture = [];
    let captured = null;
    canvas.setPointerCapture = id => { captured = id; capture.push(["set", id]); };
    canvas.hasPointerCapture = id => id === captured;
    canvas.releasePointerCapture = id => { captured = null; capture.push(["release", id]); };
    canvas.getBoundingClientRect = () => ({left: 0, top: 0});

    const WasmWebBrowser = load(class {}, win, doc, {});
    const batch = [], trace = [];
    const app = Object.assign(Object.create(WasmWebBrowser.prototype), {
        canvas, handlers: {}, touch_starts: new Map(), defer_focus_sync: false,
        wasm: {}, exports: {wasm_check_signal: () => 0}, detect: {is_firefox: true},
        resume_audio_from_gesture() {}, pump_audio() {}, gpu_watchdog_hold() { return false; },
        gpu_timer_poll() {}, gpu_timer_begin() {}, gpu_timer_end() {}, gpu_watchdog_submit() {},
        focus_keyboard_input() { trace.push("focus"); },
        do_wasm_pump() {
            if (this.defer_focus_sync) trace.push("defer");
            trace.push(batch.splice(0));
        },
        to_wasm: {
            ToWasmMouseDown: ({mouse}) => batch.push(["down", mouse.button, mouse.x, mouse.y]),
            ToWasmMouseMove: ({mouse, was_out}) => batch.push([was_out ? "out" : "move", mouse.x, mouse.y]),
            ToWasmMouseUp: ({mouse}) => {
                assert.ok(Number.isFinite(mouse.time), "release time is finite");
                batch.push(["up", mouse.button, mouse.x, mouse.y, mouse.modifiers]);
            },
            ToWasmScroll: scroll => batch.push(["wheel", scroll.scroll_x, scroll.scroll_y]),
            ToWasmAnimationFrame: () => batch.push(["frame"]),
        },
    });
    app.bind_mouse_and_touch();
    const take = () => trace.splice(0);
    const down = (button, buttons, fields) => fire(canvas, "mousedown",
        {pageX: 10, pageY: 20, clientX: 10, clientY: 20, button, buttons, ...fields});
    return {
        app, canvas, win, doc, capture, take, down,
        press(button, buttons, fields) {
            down(button, buttons, fields);
            assert.deepEqual(take(), ["defer", [["down", button, 10, 20]], "focus"]);
        },
        move(x, y, buttons, fields) { fire(win, "mousemove", {pageX: x, pageY: y, buttons, ...fields}); },
        out(x, y, buttons) { fire(win, "mouseout", {pageX: x, pageY: y, buttons}); },
        pointer(type, pointerType = "mouse", pointerId = 7) {
            if (type !== "pointerdown" && captured === pointerId) captured = null;
            fire(canvas, type, {pointerType, pointerId});
        },
        frame() { const callback = frame; frame = null; callback(16); },
    };
}

test("blur_and_visibilitychange_release_pressed_buttons_without_focus_and_are_idempotent", () => {
    for (const hide_first of [false, true]) {
        const {app, win, doc, take, press, move} = browser();
        press(0, 1);
        move(120, 80, 1, {shiftKey: true});
        fire(doc, "visibilitychange");
        assert.deepEqual(take(), [], "a visible document keeps the drag");
        const blur = () => fire(win, "blur", {ctrlKey: true});
        const hide = () => { doc.hidden = true; fire(doc, "visibilitychange"); };
        (hide_first ? hide : blur)();
        assert.deepEqual(take(), [[["move", 120, 80], ["up", 0, 120, 80, 0]]]);
        assert.equal(app.mouse_down_on_canvas, false);
        (hide_first ? blur : hide)();
        blur();
        assert.deepEqual(take(), [], "subsequent focus loss neither pumps nor focuses");
    }
});

test("mousemove_and_mouseout_reconcile_buttons_mask_and_preserve_coalesced_order", () => {
    const {app, canvas, win, take, press, move, out, frame} = browser();
    press(0, 1);
    fire(canvas, "wheel", {pageX: 25, pageY: 30, deltaX: 2, deltaY: 3, deltaMode: 0});
    move(50, 60, 1);
    move(200, 210, 0, {shiftKey: true});
    assert.deepEqual(take(), [[["wheel", 2, 3], ["move", 50, 60], ["up", 0, 50, 60, 1]]]);
    assert.equal(app.mouse_down_on_canvas, false);
    frame();
    assert.deepEqual(take(), [[["move", 200, 210], ["frame"]]]);

    press(0, 1);
    move(30, 40, undefined);
    assert.deepEqual(take(), [], "missing buttons provides no release evidence");
    assert.equal(app.mouse_down_on_canvas, true);
    out(90, 100, 0);
    assert.deepEqual(take(), [[["move", 30, 40], ["up", 0, 30, 40, 0], ["out", 90, 100]]]);

    press(0, 1);
    out(-3, 70, 1);
    fire(win, "blur");
    assert.deepEqual(take(), [[["out", -3, 70]], [["up", 0, -3, 70, 0]]],
        "a held mouseout supplies the last known exit position");
});

test("multi_button_bitmask_mapping_middle_right_lifo_and_macos_ctrl_click", () => {
    for (const [button, mask, ctrlKey] of [[1, 4, false], [2, 2, false], [3, 8, false], [2, 1, true]]) {
        const {app, take, press, move} = browser();
        press(button, mask, {ctrlKey});
        move(40, 50, mask);
        assert.deepEqual(take(), []);
        assert.equal(app.mouse_down_on_canvas, true);
        move(80, 90, 0);
        assert.deepEqual(take(), [[["move", 40, 50], ["up", button, 40, 50, 0]]]);
    }
    const {app, win, take, press, move} = browser();
    press(0, 1);
    press(1, 5);
    press(2, 7);
    move(40, 50, 5);
    assert.deepEqual(take(), [[["up", 2, 10, 20, 0]]]);
    assert.equal(app.mouse_down_on_canvas, true);
    fire(win, "blur");
    assert.deepEqual(take(), [[["move", 40, 50], ["up", 1, 40, 50, 0], ["up", 0, 40, 50, 0]]]);
    assert.equal(app.mouse_down_on_canvas, false);

    press(0, 0);
    move(60, 70, 0);
    assert.deepEqual(take(), [], "a zero mask on mousedown needs an explicit release");
    fire(win, "blur");
    assert.deepEqual(take(), [[["move", 60, 70], ["up", 0, 60, 70, 0]]]);

    press(0, 1);
    press(1, 5);
    fire(win, "mouseup", {button: 0, buttons: 0, pageX: 80, pageY: 90});
    assert.deepEqual(take(), ["defer", [["up", 1, 10, 20, 0], ["up", 0, 80, 90, 0]], "focus"]);
});

test("pointer_capture_cancel_and_lostpointercapture_race_safety", async () => {
    const {app, win, take, press, down, move, capture, pointer} = browser();
    pointer("pointerdown");
    pointer("pointerdown", "touch", 8);
    assert.deepEqual(capture, [["set", 7]]);
    press(0, 1);
    move(20, 30, 1);
    pointer("pointercancel", "touch", 8);
    pointer("lostpointercapture", "pen", 9);
    await Promise.resolve();
    assert.deepEqual(take(), [], "touch and pen leave the mouse press alone");
    pointer("pointercancel");
    assert.deepEqual(take(), [[["move", 20, 30], ["up", 0, 20, 30, 0]]], "cancel releases synchronously");

    pointer("pointerdown");
    press(0, 1);
    pointer("lostpointercapture");
    fire(win, "mouseup", {button: 0, buttons: 0, pageX: 30, pageY: 40});
    await Promise.resolve();
    assert.deepEqual(take(), ["defer", [["up", 0, 30, 40, 0]], "focus"], "the real up owns focus");

    pointer("pointerdown");
    press(0, 1);
    pointer("lostpointercapture");
    assert.deepEqual(take(), []);
    await Promise.resolve();
    assert.deepEqual(take(), [[["up", 0, 10, 20, 0]]], "a missing up is recovered once");

    pointer("pointerdown");
    press(0, 1);
    move(45, 50, 1);
    pointer("lostpointercapture");
    pointer("pointerdown");
    down(0, 1, {pageX: 80, pageY: 90});
    assert.deepEqual(take(), ["defer", [["move", 45, 50], ["up", 0, 45, 50, 0], ["down", 0, 80, 90]], "focus"]);
    await Promise.resolve();
    assert.deepEqual(take(), [], "the old capture loss cannot release the new press");
    assert.equal(app.mouse_down_on_canvas, true);
    fire(win, "blur");
    assert.deepEqual(take(), [[["up", 0, 80, 90, 0]]]);
    assert.deepEqual(capture.at(-1), ["release", 7]);
});
