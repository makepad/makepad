// A threaded build's workers start as classic scripts (wasm-bindgen's, which import their glue,
// as modules), and a page that cannot share its memory with them says why, once. A worker links
// generated kernels into its own function table.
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

const worker_source = read(new URL("./web_worker.js", import.meta.url), "utf8");

// Runs web_worker.js on a program whose exports are `exports` until its entry has returned.
async function run_worker(exports, memory) {
    const errors = [], posted = [];
    const console = {log() {}, warn() {}, error: (...parts) => errors.push(parts.join(" "))};
    // What the worker logs it posts to the page.
    const postMessage = m => m.type === "breadcrumb" ? errors.push(m.text) : posted.push(m.kind);
    const wasm = Object.assign(Object.create(WebAssembly), {
        instantiate: async () => ({exports: {__stack_pointer: {}, __wasm_init_tls() {}, ...exports}}),
    });
    // A page that is not cross-origin isolated has shared memories and no name for their buffer.
    const start = new Function("postMessage", "console", "WebAssembly", "SharedArrayBuffer", "onmessage",
        worker_source + "\nreturn onmessage;")(postMessage, console, wasm, memory.buffer.constructor);
    const module = new WebAssembly.Module(new Uint8Array([0, 0x61, 0x73, 0x6d, 1, 0, 0, 0]));
    await start({data: {request_id: 1, module, memory, tls_ptr: 0, stack_ptr: 0}});
    assert.deepEqual(posted, ["started", "finished"], errors.join("; "));
    return errors;
}

// A generated module's shape: imports a shared env.memory, exports run0(address), which stores `value`.
const kernel = value => new Uint8Array([
    0, 0x61, 0x73, 0x6d, 1, 0, 0, 0,
    1, 5, 1, 0x60, 1, 0x7f, 0,
    2, 18, 1, 3, 0x65, 0x6e, 0x76, 6, 0x6d, 0x65, 0x6d, 0x6f, 0x72, 0x79, 2, 3, 1, 0x80, 0x80, 4,
    3, 2, 1, 0,
    7, 8, 1, 4, 0x72, 0x75, 0x6e, 0x30, 0, 0,
    10, 11, 1, 9, 0, 0x20, 0, 0x41, value, 0x36, 2, 0, 0x0b,
]);

test("a_worker_links_kernels_into_its_own_table_and_reuses_emptied_slots", async () => {
    const memory = new WebAssembly.Memory({initial: 1, maximum: 4, shared: true});
    const table = new WebAssembly.Table({element: "anyfunc", initial: 5});
    let linker = null, ran = false;
    const errors = await run_worker({
        __indirect_function_table: table,
        wasm_set_kernel_linker(link, unlink) { linker = [link, unlink]; },
        wasm_thread_entrypoint() {
            const [link, unlink] = linker.map(slot => table.get(slot));
            const link_bytes = bytes => {
                new Uint8Array(memory.buffer, 1024, bytes.length).set(bytes);
                return link(1024, bytes.length);
            };
            const run = slot => { table.get(slot)(64); return new Int32Array(memory.buffer, 64, 1)[0]; };
            const a = link_bytes(kernel(11)), b = link_bytes(kernel(22));
            assert.ok(linker[0] >= 5 && linker[1] >= 5 && a >= 5 && b >= 5, "the program's own slots stay");
            assert.equal(new Set([...linker, a, b]).size, 4);
            assert.deepEqual([run(a), run(b), run(a)], [11, 22, 11]);
            unlink(a);
            assert.equal(table.get(a), null);
            memory.grow(1);
            const length = table.length;
            assert.equal(link_bytes(kernel(33)), a, "the emptied slot is used again");
            assert.deepEqual([run(a), run(b), table.length], [33, 22, length]);
            assert.equal(link_bytes(new Uint8Array([1, 2, 3])), 0, "refused code has no slot");
            assert.equal(table.length, length);
            ran = true;
        },
    }, memory);
    assert.deepEqual([ran, errors], [true, []]);
});

test("a_program_without_the_exported_table_or_without_kernels_starts_as_before", async () => {
    const memory = new WebAssembly.Memory({initial: 1, maximum: 4, shared: true});
    const table = new WebAssembly.Table({element: "anyfunc", initial: 1});
    let entries = 0;
    const wasm_thread_entrypoint = () => { entries++; };
    const wasm_set_kernel_linker = () => { throw new Error("no table to link into"); };
    assert.deepEqual(await run_worker({wasm_thread_entrypoint, wasm_set_kernel_linker}, memory), []);
    assert.deepEqual(await run_worker({wasm_thread_entrypoint, __indirect_function_table: table}, memory), []);
    assert.deepEqual([entries, table.length], [2, 1]);
});
