// A threaded build's workers start as classic scripts (wasm-bindgen's, which import their glue,
// as modules), and a page that cannot share its memory with them says why, once.
const harness = await import("makepad-web-test").catch(() => null);
const {test} = harness ?? await import("node:test");
const assert = harness?.assert ?? (await import("node:assert/strict")).default;
const read = harness?.read_text ?? (await import("node:fs")).readFileSync;
const source = read(new URL("./web.js", import.meta.url), "utf8")
    .replace(/^import .*\n/gm, "").replace(/^export /gm, "");

function browser(has_thread_support) {
    const spawned = [], errors = [];
    class Worker extends EventTarget {
        constructor(url, options) { super(); spawned.push({url, options}); }
        postMessage() {}
        terminate() {}
    }
    const console = {log() {}, warn() {}, error: (...parts) => errors.push(parts.join(" "))};
    const WasmWebBrowser = new Function("WasmBridge", "window", "document", "console", "Worker",
        source + "\nreturn WasmWebBrowser;")(class {}, new EventTarget(), {}, console, Worker);
    const app = Object.assign(Object.create(WasmWebBrowser.prototype), {
        wasm: {_has_thread_support: has_thread_support}, workers: new Map(), thread_stack_arena: [],
        exports: {}, start_signal_poll() {},
    });
    return {app, spawned, errors};
}

test("threads_start_in_classic_workers_and_bindgen_threads_in_module_workers", async () => {
    const {app, spawned, errors} = browser(true);
    for (const wasm_bindgen of [false, true]) {
        app.alloc_thread_stack = request_id => ({request_id, wasm_bindgen});
        app.create_thread({request_id: spawned.length + 1, name: "pool"});
        await Promise.resolve();
    }
    assert.deepEqual(spawned.map(({options}) => options), [{name: "pool"}, {name: "pool", type: "module"}]);
    assert.deepEqual([spawned[0].url, errors], ["./makepad_platform/web_worker.js", []]);
});

test("threaded_build_without_shared_memory_says_why_once_and_spawns_nothing", () => {
    const {app, spawned, errors} = browser(false);
    assert.deepEqual([app.js_spawn_thread(1, 0, 0, 0, 0), app.js_spawn_thread(2, 0, 0, 0, 0)], [0, 0]);
    assert.equal(spawned.length, 0);
    assert.equal(errors.length, 1, "said once");
    assert.match(errors[0], /not cross-origin isolated.*Cross-Origin-Opener-Policy: same-origin.*Cross-Origin-Embedder-Policy: require-corp/);
});
